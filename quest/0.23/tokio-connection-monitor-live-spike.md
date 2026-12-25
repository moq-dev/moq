# [M] Spike: Stateful Monitor watch cursors, atomic Connection::live snapshot, and Connection::redial in moq-tokio

## Goal

Implement as a spike in `0.23` and evaluate after implementation whether three targeted cleanups on `moq_tokio::Connection` and `Monitor`, while **keeping `Connecting` intact** (PR [moq-dev/moq#9979](https://github.com/moq-dev/moq/pull/9979) deliberately added `Connecting` so callers cannot skip `.established().await` and silently miss bad URLs or refused credentials), eliminate real misuse and downstream wrapper boilerplate:

1. Replace raw `u64` revision tokens on `Monitor::state_changed(after: u64)` and `Monitor::lifecycle_changed(after: u64)` (where passing `revision` to `lifecycle_changed` or `lifecycle_revision` to `state_changed` silently stalls or spin-loops) with stateful watch cursor handles (`monitor.watch()` / `monitor.lifecycle()`).
2. Replace `Connection`'s six separate racing `Option` getters (`version()`, `transport()`, `observed_address()`, `peer_identity()`, `draining()`, `consume_broadcast()`) with an atomic `connection.live() -> Option<Live>` snapshot read under one lock.
3. Add `Connection::redial()` so callers can trigger an immediate wake/redial on network change without tearing down and rebuilding the `Connection` (eliminating manual redial wrappers in downstreams such as `kixel-ai/code` and `moq-dev/studio`).

Because this is an **API-shape spike**, build the full change in a draft PR, evaluate the real before/after diff and ergonomics across workspace callers (`moq-relay`, `moq-cli`, `moq-gst`, `moq-ffi`, `moq-tokio` tests), and pause for a maintainer keep/revise/drop verdict before merging (never auto-merge).

Non-goals: removing `Connecting` (preserving PR [moq-dev/moq#9979](https://github.com/moq-dev/moq/pull/9979)), mirroring Rust-only `Monitor` watch cursors or `Connection::live()` in `js/net` (where `Reload` already exposes reactive `Signal`s), or duplicating [reconnect-mode-enum](/quest/0.23/reconnect-mode-enum.md).

## Plan

Decided 2026-12-24 (maintainer, `/quest-plan` API & boundary redesign audit):

- ✅ Keep `Connecting` as-is (do not revert PR [moq-dev/moq#9979](https://github.com/moq-dev/moq/pull/9979)) and spike `Monitor` stateful watch cursors + atomic `Connection::live()` snapshot + `Connection::redial()` in `0.23` (rejected: removing `Connecting`; skipping `redial()`; dropping the cleanup altogether).
- ✅ Treat this API shape as a spike and evaluate whether the real implementation is a clear net improvement before merging or dropping.

Decided 2026-12-25 (maintainer, `/quest-import` of [moq-dev/moq#13782](https://github.com/moq-dev/moq/issues/13782)): ✅ retire `quest/0.23/rust2-wasm/`, keep `js/net` hand-written until a measured `rattle2` replacement exists, and restore `js/net` cross-package parity where a counterpart exists (rejected: replacing all JS protocol packages with `snek js` now; deferring changes until `rattle2`'s WasmGC spike reports). Here, `Monitor` watch cursors and `Connection::live()` are `moq-tokio`-specific (`js/net`'s `Connection` already exposes reactive `Signal`s), while `Connection::redial()` has a direct counterpart on `@moq/net`'s exported `Connection` (`js/net/src/connection/pool.ts`, re-exported from `js/net/src/connection/index.ts`), backed by `Reload` (`js/net/src/connection/reload.ts`). Note that `Reload.#redial()` returns early when `!this.#dialing` (so it does nothing on an established session); mirroring `Connection::redial()` in `js/net` means exposing `Connection.redial()` and wiring it to wake backoff, restart an in-flight dial (`#redial()`), or trigger `Reload.handover()` when a session is already established.

Steps:

1. **Stateful `Monitor` watch cursors (`rs/moq-tokio/src/connection.rs`)**:
   - Replace `state_changed(after: u64)` / `lifecycle_changed(after: u64)` and public `Observation::{revision, lifecycle_revision}` tokens with cursor handles (e.g., `Monitor::watch(&self)` and `Monitor::lifecycle(&self)`, or `Monitor` holding its own cursor with `.changed().await` / `.poll_changed(waiter)` alongside `.current()`), matching `Monitor::presence_changed(&mut self)` which already tracks its cursor internally.
   - Verify no caller can mix full-state vs lifecycle-only cursors or forget to advance the token.
2. **Atomic `Connection::live() -> Option<Live>` (`rs/moq-tokio/src/connection.rs`)**:
   - Group the live-session properties (`version`, `transport`, `observed_address`, `peer_identity`, `draining`, `consume_broadcast`, `stats`) onto a `Live` handle snapshotted under one lock from `Connection::live(&self) -> Option<Live>`, removing the 6+ individually locking `Option` getters on `Connection` (and unifying with `Monitor::snapshot()` where it overlaps).
3. **`Connection::redial(&self)` (`rs/moq-tokio/src/connection.rs`, `rs/moq-net/src/reconnect.rs`, `js/net/src/connection/pool.ts`, `js/net/src/connection/reload.ts`)**:
   - Wire a wake/redial signal into the reconnect loop so a caller observing a network change or fresh credential can interrupt backoff (or force a replacement dial) immediately without dropping `Connection`, checking TLA+ / `klaw` reconnect invariants.
   - Mirror `redial(): void` on `@moq/net`'s exported `Connection` (`js/net/src/connection/pool.ts`), delegating to `Reload` to wake backoff, restart an in-flight dial (`#redial()`), or call `Reload.handover()` on an established session, and update `js/net/api/index.api.md` + `js/net/src/connection/reload.test.ts` per `AGENTS.md` Cross-Package Sync. Because `Connection` already exposes `retry(): void` (`js/net/src/connection/pool.ts:550`, documented as a no-op while connected or dialing so one handle never disturbs another sharing the pooled connection), the spike must define how `redial()` relates to `retry()` (extend, replace, or keep both) and state its effect on sibling handles sharing the pooled connection.
4. **Migrate workspace callers and verify**:
   - Update `moq-relay`, `moq-cli`, `moq-gst`, `moq-ffi`, `libmoq`, `moq-tokio` tests/examples, and `js/net` tests.
   - Run `just check` and `just test interop --all` if `moq-ffi` changes.
5. **Post-implementation evaluation (required before merging)**:
   - Report in the draft PR: net LOC delta, before/after diffs of real monitor/connection callers, whether `Connection::live()` feels ergonomic or adds ceremony for single-field reads (`conn.live().map(|l| l.version())`), and whether `redial()` integrates cleanly with the reconnect state machine in both `moq-tokio` and `js/net`.
   - Add a `Maintainer:` decision under PR `## Waiting` (keep all / keep a subset / revise / drop and close). Do not merge until the maintainer signs off on the implemented shape.

Public API: breaking in `moq-tokio` (and additive `redial()` in `moq-net`/`moq-tokio` and `@moq/net` `Connection`; spike in `0.23`, evaluated by maintainer before merging or closing). Wire: none.

## Related

- [Replace reconnect::Config.once with an explicit Mode enum](/quest/0.23/reconnect-mode-enum.md) - sibling `0.23` reconnect config cleanup
